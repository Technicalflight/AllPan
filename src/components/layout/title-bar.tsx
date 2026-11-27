import { useEffect, useState, type ReactNode } from "react";
import { isTauri } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { Cloud, Copy, Minus, Square, X } from "lucide-react";
import { ThemeToggle } from "@/components/layout/theme-toggle";
import { useSetTitleBarSlot } from "@/components/layout/title-bar-slot";
import { Separator } from "@/components/ui/separator";
import { SidebarTrigger } from "@/components/ui/sidebar";
import { cn } from "@/lib/utils";

const inTauri = isTauri();

/**
 * 自绘标题栏（tauri.conf.json 中 decorations: false），同时承载页面的面包屑和搜索。
 *
 * 拖拽：Tauri 只在鼠标直接落在带 data-tauri-drag-region 的元素上时拖动窗口，
 * 所以 header、插槽及 PageHeader 的容器都带这个属性，按钮、输入框等子元素正常响应点击；
 * 纯装饰元素设为 pointer-events-none，让事件落到 header 上。双击拖拽区可最大化/还原。
 */
export function TitleBar() {
  const setSlot = useSetTitleBarSlot();
  const [maximized, setMaximized] = useState(false);
  const [focused, setFocused] = useState(true);

  useEffect(() => {
    if (!inTauri) return;
    const win = getCurrentWindow();
    let disposed = false;
    const sync = () =>
      win.isMaximized().then((value) => {
        if (!disposed) setMaximized(value);
      });
    void sync();
    const pending = [
      win.onResized(() => void sync()),
      win.onFocusChanged(({ payload }) => {
        if (!disposed) setFocused(payload);
      }),
    ];
    return () => {
      disposed = true;
      for (const p of pending) void p.then((unlisten) => unlisten());
    };
  }, []);

  return (
    <header
      data-tauri-drag-region
      className={cn(
        "flex h-(--titlebar-height) shrink-0 items-center gap-1 border-b bg-sidebar pl-2 text-sidebar-foreground select-none",
        !focused && "text-muted-foreground",
      )}
    >
      <div className="pointer-events-none flex items-center gap-2 px-1.5">
        <span className="flex size-5 items-center justify-center rounded-md bg-linear-to-br from-primary to-indigo-500 text-primary-foreground shadow-sm">
          <Cloud className="size-3" strokeWidth={2.5} />
        </span>
        <span className="text-xs font-semibold tracking-tight">AllPan</span>
      </div>
      <SidebarTrigger className="size-7" />
      <Separator orientation="vertical" className="mx-1 data-[orientation=vertical]:h-4" />
      <div ref={setSlot} data-tauri-drag-region className="flex h-full min-w-0 flex-1 items-center gap-2" />
      <ThemeToggle />
      {inTauri ? <WindowControls maximized={maximized} /> : <div className="w-2" />}
    </header>
  );
}

function WindowControls({ maximized }: { maximized: boolean }) {
  const win = getCurrentWindow();
  return (
    // 只把窗口按钮抬到对话框遮罩（z-50）之上：弹窗打开时仍能最小化/关闭窗口，
    // 而面包屑、搜索框会被遮罩挡住，不会在模态期间被误操作。
    <div className="relative z-[60] ml-1 flex h-full">
      <ControlButton label="最小化" onClick={() => void win.minimize()}>
        <Minus />
      </ControlButton>
      <ControlButton label={maximized ? "向下还原" : "最大化"} onClick={() => void win.toggleMaximize()}>
        {/* 镜像后的 Copy 与 Windows 的“还原”图标一致：前景方块在左下 */}
        {maximized ? <Copy className="size-3.5! -scale-x-100" /> : <Square className="size-3.5!" />}
      </ControlButton>
      <ControlButton label="关闭" danger onClick={() => void win.close()}>
        <X />
      </ControlButton>
    </div>
  );
}

function ControlButton({
  label,
  danger,
  onClick,
  children,
}: {
  label: string;
  danger?: boolean;
  onClick: () => void;
  children: ReactNode;
}) {
  return (
    <button
      type="button"
      tabIndex={-1}
      aria-label={label}
      title={label}
      onClick={onClick}
      className={cn(
        "inline-flex h-full w-[46px] items-center justify-center transition-colors [&_svg]:size-4 [&_svg]:stroke-[1.5]",
        danger ? "hover:bg-[#c42b1c] hover:text-white active:bg-[#c42b1c]/90" : "hover:bg-foreground/10 active:bg-foreground/15",
      )}
    >
      {children}
    </button>
  );
}
