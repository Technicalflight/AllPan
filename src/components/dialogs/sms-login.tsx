import { useEffect, useRef, useState, type KeyboardEvent } from "react";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { api, errorMessage, type QrPoll } from "@/lib/api";
import { DRIVE_KINDS } from "@/lib/drive-kinds";
import { useAppActions } from "@/store/app-store";
import type { DriveAccount, DriveKind } from "@/types/drive";

declare global {
  interface Window {
    AliyunCaptchaConfig?: { region: string; prefix: string };
    initAliyunCaptcha?: (options: Record<string, unknown>) => void;
  }
}

/**
 * 123 云盘的发码被阿里云验证码 2.0 拦着（网页端 get_vcode 的 traceless 参数）。
 * SDK 只能跑在浏览器里，所以在弹窗里加载官方脚本渲染验证码弹层，
 * 把通过后的凭据回传给后端发码；region/prefix 必须在加载脚本前设置（与官方登录页一致）。
 */
let captchaSdkPromise: Promise<void> | null = null;
function loadCaptchaSdk(): Promise<void> {
  if (!captchaSdkPromise) {
    window.AliyunCaptchaConfig = { region: "cn", prefix: "1gkapk" };
    captchaSdkPromise = new Promise((resolve, reject) => {
      const script = document.createElement("script");
      script.src = "https://o.alicdn.com/captcha-frontend/aliyunCaptcha/AliyunCaptcha.js";
      script.onload = () => resolve();
      script.onerror = () => {
        captchaSdkPromise = null;
        reject(new Error("验证码组件加载失败，请检查网络"));
      };
      document.head.appendChild(script);
    });
  }
  return captchaSdkPromise;
}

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
  const { insertDrive } = useAppActions();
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
  // 123 云盘：阿里云验证码弹层绑定在隐藏按钮上，点「发送验证码」时程序化触发
  const captchaTriggerRef = useRef<HTMLButtonElement>(null);
  const captchaInstanceRef = useRef<{ destroy?: () => void } | null>(null);
  const mobileRef = useRef(mobile);
  const sent = state !== null;

  useEffect(() => {
    latest.current = { name, onDone, insertDrive };
    mobileRef.current = mobile;
  });

  useEffect(() => {
    if (countdown <= 0) return;
    const timer = window.setTimeout(() => setCountdown((c) => c - 1), 1000);
    return () => window.clearTimeout(timer);
  }, [countdown]);

  // 123 云盘：初始化阿里云验证码（popup 模式，SceneId 与官方登录页一致）
  useEffect(() => {
    if (kind !== "pan123") return;
    let disposed = false;
    void loadCaptchaSdk()
      .then(() => {
        if (disposed || !window.initAliyunCaptcha || !captchaTriggerRef.current) return;
        window.initAliyunCaptcha({
          SceneId: "nqiwjmw1",
          mode: "popup",
          element: "#pan123-captcha-trigger",
          button: "#pan123-captcha-trigger",
          // 用户过完滑块后 SDK 回传凭据；这里发码并按 SDK 约定返回业务结果
          captchaVerifyCallback: async (captchaVerifyParam: string) => {
            try {
              const next = await api.smsSend(kind, mobileRef.current.trim(), captchaVerifyParam);
              setState(next);
              setCode("");
              setCountdown(60);
              toast.success("验证码已发送，请查看短信");
              window.setTimeout(() => codeRef.current?.focus(), 0);
              return { captchaResult: true, bizResult: true };
            } catch (err) {
              setError(errorMessage(err));
              return { captchaResult: true, bizResult: false };
            }
          },
          getInstance: (instance: { destroy?: () => void } | null) => {
            captchaInstanceRef.current = instance;
          },
          language: "cn",
        });
      })
      .catch((err: unknown) => {
        setError(err instanceof Error ? err.message : "验证码初始化失败");
      });
    return () => {
      disposed = true;
      try {
        captchaInstanceRef.current?.destroy?.();
      } catch {
        // 实例可能已随页面销毁
      }
      captchaInstanceRef.current = null;
    };
  }, [kind]);

  async function send() {
    if (sending || verifying || countdown > 0) return;
    if (!mobile.trim()) {
      setError("请填写手机号");
      return;
    }
    setSending(true);
    setError(null);
    try {
      // 123 云盘的发码要先过阿里云验证码：触发弹层，真正发码在 captchaVerifyCallback 里
      if (kind === "pan123") {
        captchaTriggerRef.current?.click();
        return;
      }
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
      {/* 123 云盘：验证码弹层的触发按钮，视觉上隐藏，由「发送验证码」程序化点击 */}
      {kind === "pan123" && (
        <button
          ref={captchaTriggerRef}
          id="pan123-captcha-trigger"
          type="button"
          tabIndex={-1}
          aria-hidden="true"
          className="sr-only"
        />
      )}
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
