import { useEffect, useRef, useState, type HTMLAttributes } from "react";
import { isTauri } from "@tauri-apps/api/core";
import { getCurrentWebview } from "@tauri-apps/api/webview";

type DropHandlers = Pick<HTMLAttributes<HTMLElement>, "onDragEnter" | "onDragOver" | "onDragLeave" | "onDrop">;

const NO_HANDLERS: DropHandlers = {};

/**
 * 文件拖放上传。Tauri 窗口默认拦截 HTML5 drop（dragDropEnabled），
 * 只能通过 webview 事件拿到本地路径（文件和文件夹都可以）。
 * 浏览器预览拿不到本地路径，无法上传，所以不处理。
 */
export function useFileDrop(onDrop: (paths: string[]) => void) {
  const [dragging, setDragging] = useState(false);
  const onDropRef = useRef(onDrop);
  const inTauri = isTauri();

  useEffect(() => {
    onDropRef.current = onDrop;
  });

  useEffect(() => {
    if (!inTauri) return;
    let unlisten: (() => void) | undefined;
    let disposed = false;
    getCurrentWebview()
      .onDragDropEvent(({ payload }) => {
        if (payload.type === "enter" || payload.type === "over") {
          setDragging(true);
        } else if (payload.type === "leave") {
          setDragging(false);
        } else {
          setDragging(false);
          if (payload.paths.length) onDropRef.current(payload.paths);
        }
      })
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [inTauri]);

  return { dragging, handlers: NO_HANDLERS };
}
