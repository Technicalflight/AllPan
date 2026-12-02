import { useEffect, useRef, useState } from "react";
import { Loader2, RefreshCw } from "lucide-react";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { api, errorMessage, type QrPoll } from "@/lib/api";
import { useAppActions } from "@/store/app-store";
import type { DriveAccount, DriveKind } from "@/types/drive";

const POLL_MS = 2000;
/** 百度轮询慢一点没关系，接口本身是长轮询 */
const BAIDU_POLL_MS = 1500;

type Phase = "loading" | "waiting" | "scanned" | "expired" | "canceled" | "error";

const SCANNING_HINTS: Record<DriveKind, string> = {
  alipan: "打开阿里云盘 App，扫描二维码登录",
  pan115: "打开 115 生活 App 扫码并确认登录",
  baidu: "打开百度网盘 App，扫描二维码登录",
  quark: "打开夸克 App，扫描二维码登录",
  uc: "",
  pan123: "",
  lanzou: "",
  lanzouclassic: "",
  xunlei: "",
  c139: "",
  guangya: "",
  tianyi: "",
  onedrive: "",
  gdrive: "",
  dropbox: "",
  box: "",
  baiduopen: "",
  webdav: "",
  local: "",
};

interface QrLoginProps {
  kind: DriveKind;
  /** 添加后的网盘显示名称，确认登录时读取最新值 */
  name: string;
  onDone: (drive: DriveAccount) => void;
}

interface QrState {
  /** <img> 的 data URI */
  image: string;
  /** alipan 专用参数 */
  alipan?: { t: number; ck: string };
  /** 其他网盘的会话状态，原样传回后端 */
  state?: unknown;
}

export function QrLogin({ kind, name, onDone }: QrLoginProps) {
  const { insertDrive } = useAppActions();
  const [attempt, setAttempt] = useState(0);
  const [session, setSession] = useState<QrState | null>(null);
  const [phase, setPhase] = useState<Phase>("loading");
  const [error, setError] = useState<string | null>(null);
  const latest = useRef({ name, onDone, insertDrive });

  useEffect(() => {
    latest.current = { name, onDone, insertDrive };
  });

  useEffect(() => {
    let cancelled = false;
    setSession(null);
    setPhase("loading");
    setError(null);
    const start =
      kind === "alipan"
        ? api.alipanQrStart().then((s) => ({
            image: `data:image/svg+xml;charset=utf-8,${encodeURIComponent(s.svg)}`,
            alipan: { t: s.t, ck: s.ck },
          }))
        : api.qrStart(kind).then((s) => ({ image: s.image, state: s.state as unknown }));
    start.then(
      (s) => {
        if (cancelled) return;
        setSession(s);
        setPhase("waiting");
      },
      (e: unknown) => {
        if (cancelled) return;
        setError(errorMessage(e));
        setPhase("error");
      },
    );
    return () => {
      cancelled = true;
    };
  }, [attempt, kind]);

  useEffect(() => {
    if (!session) return;
    let cancelled = false;
    let timer: number | undefined;
    const tick = async () => {
      try {
        const res: QrPoll =
          session.alipan
            ? await api.alipanQrPoll(session.alipan.t, session.alipan.ck, latest.current.name)
            : await api.qrPoll(kind, session.state, latest.current.name);
        if (res.status === "confirmed") {
          // 账号已在后端添加，即使对话框已关闭也要同步到列表
          latest.current.insertDrive(res.drive);
          toast.success(`已添加「${res.drive.name}」`);
          if (!cancelled) latest.current.onDone(res.drive);
          return;
        }
        if (cancelled) return;
        setPhase(res.status);
        if (res.status === "waiting" || res.status === "scanned") {
          timer = window.setTimeout(tick, kind === "baidu" ? BAIDU_POLL_MS : POLL_MS);
        }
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
  }, [session, kind]);

  const stopped = phase === "expired" || phase === "canceled" || phase === "error";

  return (
    <div className="grid justify-items-center gap-3 py-1">
      <div className="relative size-48 overflow-hidden rounded-lg border bg-white">
        {session ? (
          <img src={session.image} alt="登录二维码" className="size-full" draggable={false} />
        ) : (
          !stopped && (
            <div className="flex size-full items-center justify-center bg-muted">
              <Loader2 className="size-6 animate-spin text-muted-foreground" />
            </div>
          )
        )}
        {stopped && (
          <div className="absolute inset-0 flex flex-col items-center justify-center gap-2 bg-background/90 p-3 text-center">
            <p className="text-sm font-medium">
              {phase === "expired" ? "二维码已过期" : phase === "canceled" ? "已在手机上取消登录" : "获取登录状态失败"}
            </p>
            <Button type="button" size="sm" variant="outline" onClick={() => setAttempt((a) => a + 1)}>
              <RefreshCw />
              刷新二维码
            </Button>
          </div>
        )}
      </div>
      {phase === "error" && error ? (
        <p role="alert" className="max-w-sm text-center text-xs text-destructive">
          {error}
        </p>
      ) : (
        <p className="text-sm text-muted-foreground">
          {stopped ? "点击刷新后重新扫码" : phase === "scanned" ? "已扫码，请在手机上确认登录" : SCANNING_HINTS[kind]}
        </p>
      )}
    </div>
  );
}
