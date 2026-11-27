import { useId, useState, type FormEvent } from "react";
import { Check, Copy, RefreshCw } from "lucide-react";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { api, errorMessage, type ShareLink } from "@/lib/api";
import type { DriveFile } from "@/types/drive";

const EXPIRY_ITEMS = [
  { value: "1", label: "1 天" },
  { value: "7", label: "7 天" },
  { value: "30", label: "30 天" },
  { value: "forever", label: "永久有效" },
];

// 去掉容易看错的 0/o、1/l
const CODE_CHARS = "abcdefghijkmnpqrstuvwxyz23456789";
const CODE_PATTERN = /^[A-Za-z0-9]{4}$/;

function randomCode(): string {
  const buf = new Uint32Array(4);
  crypto.getRandomValues(buf);
  return Array.from(buf, (n) => CODE_CHARS[n % CODE_CHARS.length]).join("");
}

async function copyText(text: string) {
  try {
    await navigator.clipboard.writeText(text);
  } catch {
    // 剪贴板 API 不可用时退回旧方法
    const area = document.createElement("textarea");
    area.value = text;
    area.style.position = "fixed";
    area.style.opacity = "0";
    document.body.appendChild(area);
    area.select();
    const ok = document.execCommand("copy");
    area.remove();
    if (!ok) throw new Error("无法写入剪贴板");
  }
}

function shareText(link: ShareLink): string {
  return link.password ? `链接：${link.url}\n提取码：${link.password}` : link.url;
}

interface ShareDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  driveId: string;
  files: DriveFile[];
}

export function ShareDialog({ open, onOpenChange, driveId, files }: ShareDialogProps) {
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="sm:max-w-md">
        <ShareForm driveId={driveId} files={files} />
      </DialogContent>
    </Dialog>
  );
}

function ShareForm({ driveId, files }: { driveId: string; files: DriveFile[] }) {
  const id = useId();
  const [expiry, setExpiry] = useState("7");
  const [withCode, setWithCode] = useState(true);
  const [code, setCode] = useState(randomCode);
  const [error, setError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);
  const [link, setLink] = useState<ShareLink | null>(null);
  const [copied, setCopied] = useState(false);
  const title = files.length === 1 ? `分享「${files[0].name}」` : `分享 ${files.length} 项`;

  async function submit(e: FormEvent) {
    e.preventDefault();
    if (submitting) return;
    if (withCode && !CODE_PATTERN.test(code)) {
      setError("提取码须为 4 位字母或数字");
      return;
    }
    setError(null);
    setSubmitting(true);
    try {
      const created = await api.shareFiles(
        driveId,
        files.map((f) => f.fid),
        { expireDays: expiry === "forever" ? null : Number(expiry), password: withCode ? code : null },
      );
      setLink(created);
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setSubmitting(false);
    }
  }

  async function copy(target: ShareLink) {
    try {
      await copyText(shareText(target));
      setCopied(true);
      toast.success("已复制到剪贴板");
    } catch (err) {
      toast.error("复制失败", { description: errorMessage(err) });
    }
  }

  if (link) {
    return (
      <div className="grid gap-4">
        <DialogHeader>
          <DialogTitle>{title}</DialogTitle>
          <DialogDescription>分享链接已创建{link.expiresAt ? `，${link.expiresAt} 前有效` : "，永久有效"}。</DialogDescription>
        </DialogHeader>
        <div className="grid gap-2">
          <Label htmlFor={`${id}-url`}>链接</Label>
          <Input id={`${id}-url`} value={link.url} readOnly onFocus={(e) => e.currentTarget.select()} />
        </div>
        {link.password && (
          <div className="grid gap-2">
            <Label htmlFor={`${id}-pwd`}>提取码</Label>
            <Input
              id={`${id}-pwd`}
              value={link.password}
              readOnly
              className="font-mono tracking-widest"
              onFocus={(e) => e.currentTarget.select()}
            />
          </div>
        )}
        {link.warning && (
          <p role="status" className="rounded-md bg-amber-500/10 px-3 py-2 text-xs text-amber-600 dark:text-amber-400">
            {link.warning}
          </p>
        )}
        <DialogFooter>
          <DialogClose render={<Button type="button" variant="outline" />}>完成</DialogClose>
          <Button type="button" onClick={() => void copy(link)}>
            {copied ? <Check /> : <Copy />}
            {link.password ? "复制链接和提取码" : "复制链接"}
          </Button>
        </DialogFooter>
      </div>
    );
  }

  return (
    <form onSubmit={submit} className="grid gap-4">
      <DialogHeader>
        <DialogTitle>{title}</DialogTitle>
        <DialogDescription>创建分享链接，拿到链接的人可以查看和保存这些文件。</DialogDescription>
      </DialogHeader>

      <fieldset disabled={submitting} className="grid gap-4">
        <div className="grid gap-2">
          <Label>有效期</Label>
          <Select items={EXPIRY_ITEMS} value={expiry} onValueChange={(v) => v && setExpiry(String(v))}>
            <SelectTrigger className="w-full">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {EXPIRY_ITEMS.map((item) => (
                <SelectItem key={item.value} value={item.value}>
                  {item.label}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </div>

        <div className="grid gap-2">
          <div className="flex items-center justify-between">
            <Label htmlFor={`${id}-code`}>提取码</Label>
            <Switch checked={withCode} onCheckedChange={setWithCode} aria-label="设置提取码" />
          </div>
          {withCode ? (
            <div className="flex gap-2">
              <Input
                id={`${id}-code`}
                value={code}
                maxLength={4}
                autoComplete="off"
                spellCheck={false}
                className="font-mono tracking-widest"
                aria-invalid={error && !CODE_PATTERN.test(code) ? true : undefined}
                onChange={(e) => setCode(e.target.value.trim())}
              />
              <Button type="button" variant="outline" onClick={() => setCode(randomCode())}>
                <RefreshCw />
                换一个
              </Button>
            </div>
          ) : (
            <p className="text-xs text-muted-foreground">不设提取码，任何拿到链接的人都能直接访问。</p>
          )}
        </div>
      </fieldset>

      {error && (
        <p role="alert" className="rounded-md bg-destructive/10 px-3 py-2 text-sm text-destructive">
          {error}
        </p>
      )}

      <DialogFooter>
        <DialogClose render={<Button type="button" variant="outline" />}>取消</DialogClose>
        <Button type="submit" disabled={submitting}>
          {submitting ? "正在创建…" : "创建链接"}
        </Button>
      </DialogFooter>
    </form>
  );
}
