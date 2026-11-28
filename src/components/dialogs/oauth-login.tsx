import { useEffect, useRef, useState } from "react";
import { ExternalLink, Loader2 } from "lucide-react";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { api, errorMessage } from "@/lib/api";
import { useAppStore } from "@/store/app-store";
import type { DriveAccount, DriveKind } from "@/types/drive";

const POLL_MS = 1500;

/** 各家 OAuth 的提示语；组件只给 onedrive / gdrive 用 */
const OAUTH_HINTS: Partial<Record<DriveKind, string>> = {
  onedrive: "点击下方按钮后会打开 Microsoft 登录页，授权完成会自动跳回本机",
  gdrive: "点击下方按钮后会打开 Google 登录页，授权完成会自动跳回本机",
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
  const { insertDrive } = useAppStore();
  const [phase, setPhase] = useState<Phase>("idle");
  const [error, setError] = useState<string | null>(null);
  const latest = useRef({ name, onDone, insertDrive });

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
    // 先打开浏览器授权页（后端 oauth_start 里做），成功后进入轮询
    try {
      await api.oauthStart(kind);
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
