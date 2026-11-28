import { useEffect, useState } from "react";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { api, errorMessage } from "@/lib/api";

interface BaiduSmsVerifyDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  driveId: string;
  /** 验证通过后回调：重新执行刚才被风控拦下的操作 */
  onVerified: () => void;
}

export function BaiduSmsVerifyDialog({
  open,
  onOpenChange,
  driveId,
  onVerified,
}: BaiduSmsVerifyDialogProps) {
  const [phone, setPhone] = useState<string | null>(null);
  const [sent, setSent] = useState(false);
  const [code, setCode] = useState("");
  const [busy, setBusy] = useState(false);

  // 打开时询问可用验证方式，拿到绑定手机号用于展示
  useEffect(() => {
    if (!open) return;
    setPhone(null);
    setSent(false);
    setCode("");
    void api.baiduVerifySmsInfo(driveId).then(setPhone, (e: unknown) => {
      setPhone("");
      toast.error("读取安全验证信息失败", { description: errorMessage(e) });
    });
  }, [open, driveId]);

  async function submit() {
    if (busy || !sent || code.trim().length === 0) return;
    setBusy(true);
    try {
      await api.baiduVerifySmsCheck(driveId, code.trim());
      onOpenChange(false);
      onVerified();
    } catch (e) {
      toast.error("验证码校验失败", { description: errorMessage(e) });
    } finally {
      setBusy(false);
    }
  }

  async function send() {
    if (busy) return;
    setBusy(true);
    try {
      await api.baiduVerifySmsSend(driveId);
      setSent(true);
      toast.success("验证码已发送，请查收短信");
    } catch (e) {
      toast.error("发送验证码失败", { description: errorMessage(e) });
    } finally {
      setBusy(false);
    }
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>百度安全验证</DialogTitle>
          <DialogDescription>
            清空回收站属于敏感操作，百度要求先通过短信验证。验证码将发送到 {phone || "账号绑定手机"}。
          </DialogDescription>
        </DialogHeader>
        {sent && (
          <Input
            value={code}
            inputMode="numeric"
            placeholder="6 位短信验证码"
            onChange={(e) => setCode(e.target.value)}
            onKeyDown={(e) => e.key === "Enter" && void submit()}
          />
        )}
        <DialogFooter>
          {sent ? (
            <>
              <Button variant="outline" disabled={busy} onClick={() => void send()}>
                重新发送
              </Button>
              <Button disabled={busy || code.trim().length === 0} onClick={() => void submit()}>
                验证并重试
              </Button>
            </>
          ) : (
            <Button disabled={busy} onClick={() => void send()}>
              发送验证码
            </Button>
          )}
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
