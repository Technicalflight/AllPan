import { useEffect, useRef, useState } from "react";
import { ExternalLink, Loader2 } from "lucide-react";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { api, errorMessage } from "@/lib/api";
import { DRIVE_KINDS } from "@/lib/drive-kinds";
import { useAppActions } from "@/store/app-store";
import type { DriveAccount, DriveKind } from "@/types/drive";

const POLL_MS = 1500;

/** 各家 OAuth 的提示语；组件只给 needsProxy 的网盘用 */
const OAUTH_HINTS: Partial<Record<DriveKind, string>> = {
  onedrive: "点击下方按钮后会打开 Microsoft 登录页，授权完成会自动跳回本机",
  gdrive: "点击下方按钮后会打开 Google 登录页，授权完成会自动跳回本机",
  dropbox: "点击下方按钮后会打开 Dropbox 登录页，授权完成会自动跳回本机",
  box: "点击下方按钮后会打开 Box 登录页，授权完成会自动跳回本机",
};

interface OAuthLoginProps {
  kind: DriveKind;
  /** 添加后的网盘显示名称，确认登录时读取最新值 */
  name: string;
  onDone: (drive: DriveAccount) => void;
}

type Phase = "idle" | "waiting" | "error";

/** 浏览器 OAuth 授权登录（OneDrive / Google Drive） */
export function OAuthLogin({ kind, name, onDone }: OAuthLoginProps) {
  const { insertDrive } = useAppActions();
  const [phase, setPhase] = useState<Phase>("idle");
  const [error, setError] = useState<string | null>(null);
  // 用户自有应用凭据（百度开放平台等）：授权前填 appKey/appSecret
  const [appKey, setAppKey] = useState("");
  const [appSecret, setAppSecret] = useState("");
  const latest = useRef({ name, onDone, insertDrive });
  // 该网盘是否要求用户先填自有应用凭据
  const needsAppCredentials = DRIVE_KINDS[kind]?.fields.some((f) => f.key === "appKey");

  useEffect(() => {
    latest.current = { name, onDone, insertDrive };
  });

  // 等待期间轮询回调结果；确认后账号已在后端添加好
  useEffect(() => {
    if (phase !== "waiting") return;
    let cancelled = false;
    let timer: number | undefined;
    const tick = async () => {
      try {
        const res = await api.oauthPoll(kind, latest.current.name);
        if (res.status === "confirmed") {
          latest.current.insertDrive(res.drive);
          toast.success(`已添加「${res.drive.name}」`);
          if (!cancelled) latest.current.onDone(res.drive);
          return;
        }
        if (cancelled) return;
        timer = window.setTimeout(tick, POLL_MS);
      } catch (e) {
        if (cancelled) return;
        setError(errorMessage(e));
        setPhase("error");
      }
    };
    timer = window.setTimeout(tick, POLL_MS);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [phase, kind]);

  async function start() {
    setError(null);
    if (needsAppCredentials && (!appKey.trim() || !appSecret.trim())) {
      setError("请先填写你在开放平台注册的应用 Key 和 Secret");
      return;
    }
    try {
      await api.oauthStart(kind, { appKey: appKey.trim(), appSecret: appSecret.trim() });
      setPhase("waiting");
    } catch (e) {
      setError(errorMessage(e));
      setPhase("error");
    }
  }

  return (
    <div className="grid justify-items-center gap-3 py-6">
      <div className="flex size-28 items-center justify-center rounded-lg border bg-muted/40">
        {phase === "waiting" ? (
          <Loader2 className="size-7 animate-spin text-muted-foreground" />
        ) : (
          <ExternalLink className="size-9 text-muted-foreground" />
        )}
      </div>
      <p className="max-w-sm text-center text-sm text-muted-foreground">
        {phase === "waiting" ? "等待浏览器授权完成…完成授权后这个页面会自动继续" : OAUTH_HINTS[kind]}
      </p>
      {DRIVE_KINDS[kind]?.needsProxy && (
        <div className="max-w-sm rounded-md border border-amber-500/40 bg-amber-500/10 px-3 py-2.5 text-xs leading-relaxed text-amber-700 dark:text-amber-400">
          <p className="font-medium">此网盘在国内网络下需要代理访问</p>
          <ul className="mt-1 list-disc space-y-0.5 pl-4">
            <li>登录前：开启代理工具的「系统代理」或 TUN 模式</li>
            <li>浏览器能打开登录页 ≠ 应用能连上接口，两者是分开的</li>
            <li>提示「换取令牌失败」时，通常是 AllPan 没走到代理</li>
          </ul>
        </div>
      )}
      {needsAppCredentials && phase !== "waiting" && (
        <div className="grid w-full max-w-sm gap-2">
          <div className="grid gap-1.5">
            <label className="text-xs font-medium" htmlFor={`${kind}-appkey`}>
              应用 API Key（pan.baidu.com/union 注册应用后获得）
            </label>
            <input
              id={`${kind}-appkey`}
              className="h-8 rounded-md border bg-background px-2 text-sm"
              value={appKey}
              onChange={(e) => setAppKey(e.target.value)}
              autoComplete="off"
              spellCheck={false}
            />
          </div>
          <div className="grid gap-1.5">
            <label className="text-xs font-medium" htmlFor={`${kind}-appsecret`}>
              应用 Secret
            </label>
            <input
              id={`${kind}-appsecret`}
              type="password"
              className="h-8 rounded-md border bg-background px-2 text-sm"
              value={appSecret}
              onChange={(e) => setAppSecret(e.target.value)}
              autoComplete="off"
            />
          </div>
          <p className="text-xs text-muted-foreground">
            注册应用时回调地址填 http://localhost:53682/
          </p>
        </div>
      )}
      {phase !== "waiting" && (
        <Button type="button" onClick={start}>
          <ExternalLink />
          打开浏览器登录
        </Button>
      )}
      {phase === "error" && error && (
        <p role="alert" className="max-w-sm text-center text-xs text-destructive">
          {error}
        </p>
      )}
      {phase === "error" && (
        <Button type="button" variant="outline" onClick={start}>
          重试
        </Button>
      )}
    </div>
  );
}
