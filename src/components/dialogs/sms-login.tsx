import { useEffect, useRef, useState, type KeyboardEvent } from "react";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { api, errorMessage, type QrPoll } from "@/lib/api";
import { DRIVE_KINDS } from "@/lib/drive-kinds";
import { useAppStore } from "@/store/app-store";
import type { DriveAccount, DriveKind } from "@/types/drive";

interface SmsLoginProps {
  kind: DriveKind;
  /** 添加后的网盘显示名称，确认登录时读取最新值 */
  name: string;
  /** 预填的手机号（密码登录被要求短信验证时带过来） */
  initialMobile?: string;
  /** 额外的提示，显示在表单上方 */
  notice?: string;
  onDone: (drive: DriveAccount) => void;
}

/** 回车触发对应按钮；拦住默认行为，免得冒泡成外层添加网盘表单的提交 */
function onEnter(action: () => void) {
  return (e: KeyboardEvent) => {
    if (e.key !== "Enter" || e.nativeEvent.isComposing) return;
    e.preventDefault();
    e.stopPropagation();
    action();
  };
}

/**
 * 手机验证码登录：手机号 → 发码 → 填码确认（确认后账号已在后端添加好）。
 * 这个组件放在添加网盘弹窗的表单里，所以自己不能再用 <form>：表单嵌套时按钮提交的是哪个表单
 * 不可靠，一旦触发原生提交整个页面会重新加载，弹窗就没了。按钮全部是 type="button"。
 */
export function SmsLogin({ kind, name, initialMobile = "", notice, onDone }: SmsLoginProps) {
  const { insertDrive } = useAppStore();
  const label = DRIVE_KINDS[kind].label;
  const [mobile, setMobile] = useState(initialMobile);
  const [code, setCode] = useState("");
  const [state, setState] = useState<unknown>(null);
  const [sending, setSending] = useState(false);
  const [verifying, setVerifying] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [countdown, setCountdown] = useState(0);
  const latest = useRef({ name, onDone, insertDrive });
  const codeRef = useRef<HTMLInputElement>(null);
  const sent = state !== null;

  useEffect(() => {
    latest.current = { name, onDone, insertDrive };
  });

  useEffect(() => {
    if (countdown <= 0) return;
    const timer = window.setTimeout(() => setCountdown((c) => c - 1), 1000);
    return () => window.clearTimeout(timer);
  }, [countdown]);

  async function send() {
    if (sending || verifying || countdown > 0) return;
    if (!mobile.trim()) {
      setError("请填写手机号");
      return;
    }
    setSending(true);
    setError(null);
    try {
      const next = await api.smsSend(kind, mobile.trim());
      setState(next);
      setCode("");
      setCountdown(60);
      toast.success("验证码已发送，请查看短信");
      // 输入框刚解除禁用，等这一帧渲染完再聚焦
      window.setTimeout(() => codeRef.current?.focus(), 0);
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setSending(false);
    }
  }

  async function verify() {
    if (verifying || !sent) return;
    if (!code.trim()) {
      setError("请填写验证码");
      return;
    }
    setVerifying(true);
    setError(null);
    try {
      const res: QrPoll = await api.smsVerify(kind, state, code.trim(), latest.current.name);
      if (res.status !== "confirmed") throw new Error("登录未完成，请重试");
      latest.current.insertDrive(res.drive);
      toast.success(`已添加「${res.drive.name}」`);
      latest.current.onDone(res.drive);
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setVerifying(false);
    }
  }

  return (
    <div className="grid gap-4">
      {notice && <p className="rounded-md bg-primary/8 px-3 py-2 text-xs text-primary">{notice}</p>}

      <div className="grid gap-2">
        <Label htmlFor={`${kind}-sms-mobile`}>手机号</Label>
        <div className="flex gap-2">
          <Input
            id={`${kind}-sms-mobile`}
            value={mobile}
            placeholder={`${label}绑定的手机号`}
            autoComplete="off"
            inputMode="tel"
            disabled={verifying}
            onChange={(e) => setMobile(e.target.value)}
            onKeyDown={onEnter(() => void send())}
          />
          <Button
            type="button"
            variant="outline"
            disabled={sending || verifying || countdown > 0}
            className="w-28 shrink-0 tabular-nums"
            onClick={() => void send()}
          >
            {countdown > 0 ? `${countdown}s 后重发` : sending ? "发送中…" : sent ? "重新发送" : "发送验证码"}
          </Button>
        </div>
      </div>

      <div className="grid gap-2">
        <Label htmlFor={`${kind}-sms-code`}>验证码</Label>
        <Input
          ref={codeRef}
          id={`${kind}-sms-code`}
          value={code}
          placeholder={sent ? "短信里的验证码" : "先发送验证码"}
          autoComplete="one-time-code"
          inputMode="numeric"
          maxLength={8}
          disabled={!sent || verifying}
          className="font-mono tracking-widest"
          onChange={(e) => setCode(e.target.value.replace(/\s/g, ""))}
          onKeyDown={onEnter(() => void verify())}
        />
        {sent && (
          <p className="text-xs text-muted-foreground">
            验证码已发送到 {mobile.trim()}，几分钟内有效
          </p>
        )}
      </div>

      {error && (
        <p role="alert" className="rounded-md bg-destructive/10 px-3 py-2 text-sm text-destructive">
          {error}
        </p>
      )}

      <Button type="button" disabled={!sent || verifying || !code.trim()} onClick={() => void verify()}>
        {verifying ? "正在登录…" : "确认登录"}
      </Button>
    </div>
  );
}
