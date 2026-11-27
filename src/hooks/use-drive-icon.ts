import { useEffect, useState } from "react";
import { api } from "@/lib/api";
import type { DriveKind } from "@/types/drive";

// 同一种网盘在侧边栏、对话框等处多次出现，整个会话只请求一次
const pending = new Map<DriveKind, Promise<string | null>>();
const resolved = new Map<DriveKind, string | null>();

function load(kind: DriveKind): Promise<string | null> {
  let p = pending.get(kind);
  if (!p) {
    // 获取失败（离线、官网改版）时返回 null，调用方显示内置图标
    p = api.driveIcon(kind).catch(() => null);
    p.then((src) => resolved.set(kind, src));
    pending.set(kind, p);
  }
  return p;
}

/** 网盘官网图标的 data URL；还没取到或取不到时为 null。本地磁盘没有官网图标 */
export function useDriveIcon(kind: DriveKind): string | null {
  const [loaded, setLoaded] = useState<{ kind: DriveKind; src: string | null } | null>(null);

  useEffect(() => {
    if (kind === "local" || kind === "webdav" || resolved.has(kind)) return;
    let cancelled = false;
    void load(kind).then((src) => {
      if (!cancelled) setLoaded({ kind, src });
    });
    return () => {
      cancelled = true;
    };
  }, [kind]);

  if (resolved.has(kind)) return resolved.get(kind) ?? null;
  return loaded?.kind === kind ? loaded.src : null;
}
